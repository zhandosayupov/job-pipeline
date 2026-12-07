from jobpipe.worker.scan import scan_form


def test_greenhouse_checkbox_fieldset_takes_its_legend_as_the_question():
    # Stripe, 2026-12-07: the question was asked as "question_70013190[]".
    html = ('<form><fieldset class="checkbox" id="question_70013190[]" aria-required="true">'
            '<legend class="label">Please select the country or countries you anticipate working in. '
            '<span class="required">*</span></legend>'
            '<div><input type="checkbox" id="q_1" name="question_70013190[]" value="1"><label for="q_1">Germany</label>'
            '</div><div><input type="checkbox" id="q_2" name="question_70013190[]" value="2">'
            '<label for="q_2">Poland</label></div></fieldset></form>')
    [f] = scan_form(html)
    assert f.label.startswith("Please select the country") and f.kind == "checkboxes"
    assert f.options == ["Germany", "Poland"] and f.required
